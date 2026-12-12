//! Web Mercator projection and the rstar spatial index over geotagged photos.
#![allow(dead_code)] // consumed by MapState (map/mod.rs) from Task 8; remove then

use std::path::PathBuf;

use rstar::{AABB, RTree, RTreeObject};

/// Latitude clamp for Web Mercator (the projection is undefined at poles).
const MAX_LATITUDE: f64 = 85.05112878;

/// A geotagged photo in map memory. `file_size`/`mtime` live only in the
/// persistent cache entry, not here.
#[derive(Clone, Debug, PartialEq)]
pub struct GeoPhoto {
    pub path: PathBuf,
    pub lat: f64,
    pub lon: f64,
    /// Normalized Web Mercator in [0, 1], y increasing southward.
    pub mercator: [f64; 2],
    /// EXIF capture time (naive unix seconds) or file mtime fallback.
    pub timestamp: i64,
    /// EXIF orientation tag, 1..=8.
    pub orientation: u8,
}

/// Normalized Web Mercator `[0.0, 1.0]` for a lat/lon. Latitude is clamped
/// to the Mercator limit; longitude wraps into [-180, 180].
pub fn latlon_to_mercator(lat: f64, lon: f64) -> [f64; 2] {
    let lat = lat.clamp(-MAX_LATITUDE, MAX_LATITUDE);
    let lon = ((lon + 180.0).rem_euclid(360.0)) - 180.0;
    let x = (lon + 180.0) / 360.0;
    let lat_rad = lat.to_radians();
    let y = (1.0 - ((lat_rad.tan() + 1.0 / lat_rad.cos()).ln() / std::f64::consts::PI)) / 2.0;
    [x, y]
}

/// Mercator radius corresponding to `radius_px` screen pixels across a
/// viewport spanning `bounds` (x span used; y span scales identically in
/// Web Mercator at a given zoom). Degenerate widths fall back to 1 px.
pub fn hover_radius_mercator(
    bounds_min: [f64; 2],
    bounds_max: [f64; 2],
    rect_width_px: f32,
    radius_px: f32,
) -> f64 {
    let span = (bounds_max[0] - bounds_min[0]).abs();
    span * f64::from(radius_px) / f64::from(rect_width_px.max(1.0))
}

pub fn mercator_to_latlon(p: [f64; 2]) -> (f64, f64) {
    let lon = p[0] * 360.0 - 180.0;
    let lat = (2.0 * (std::f64::consts::PI * (1.0 - 2.0 * p[1])).exp().atan()
        - std::f64::consts::FRAC_PI_2)
        .to_degrees();
    (lat, lon)
}

#[derive(Clone, Debug)]
struct PointEntry {
    point: [f64; 2],
    index: u32,
}

impl RTreeObject for PointEntry {
    type Envelope = AABB<[f64; 2]>;

    fn envelope(&self) -> Self::Envelope {
        AABB::from_point(self.point)
    }
}

fn rect(min: [f64; 2], max: [f64; 2]) -> AABB<[f64; 2]> {
    AABB::from_corners(
        [min[0].min(max[0]), min[1].min(max[1])],
        [min[0].max(max[0]), min[1].max(max[1])],
    )
}

/// Photos plus an R-tree over their mercator points. All queries
/// post-filter by the active timestamp range (inclusive both ends).
pub struct SpatialIndex {
    photos: Vec<GeoPhoto>,
    tree: RTree<PointEntry>,
}

impl SpatialIndex {
    pub fn new() -> Self {
        Self {
            photos: Vec::new(),
            tree: RTree::new(),
        }
    }

    pub fn clear(&mut self) {
        self.photos.clear();
        self.tree = RTree::new();
    }

    pub fn len(&self) -> usize {
        self.photos.len()
    }

    pub fn is_empty(&self) -> bool {
        self.photos.is_empty()
    }

    pub fn photos(&self) -> &[GeoPhoto] {
        &self.photos
    }

    pub fn push(&mut self, photo: GeoPhoto) {
        let Ok(index) = u32::try_from(self.photos.len()) else {
            return;
        };
        let point = photo.mercator;
        self.photos.push(photo);
        self.tree.insert(PointEntry { point, index });
    }

    /// Rebuild the tree from scratch (bulk load) — called on scan completion.
    pub fn bulk_rebuild(&mut self) {
        self.tree = RTree::bulk_load(
            self.photos
                .iter()
                .enumerate()
                .filter_map(|(i, photo)| {
                    u32::try_from(i).ok().map(|index| PointEntry {
                        point: photo.mercator,
                        index,
                    })
                })
                .collect(),
        );
    }

    fn in_range(&self, index: u32, range: (i64, i64)) -> bool {
        self.photos
            .get(index as usize)
            .is_some_and(|photo| photo.timestamp >= range.0 && photo.timestamp <= range.1)
    }

    pub fn query_viewport(&self, min: [f64; 2], max: [f64; 2], range: (i64, i64)) -> Vec<u32> {
        let mut hits: Vec<u32> = self
            .tree
            .locate_in_envelope(&rect(min, max))
            .filter(|entry| self.in_range(entry.index, range))
            .map(|entry| entry.index)
            .collect();
        hits.sort_unstable();
        hits
    }

    /// Nearest photos to `point` within `radius` (mercator units), nearest
    /// first; equal distances break ties by path so stacks are stable.
    pub fn query_nearest_stack(&self, point: [f64; 2], radius: f64, range: (i64, i64)) -> Vec<u32> {
        let envelope = rect(
            [point[0] - radius, point[1] - radius],
            [point[0] + radius, point[1] + radius],
        );
        let mut hits: Vec<u32> = self
            .tree
            .locate_in_envelope(&envelope)
            .filter(|entry| self.in_range(entry.index, range))
            .map(|entry| entry.index)
            .collect();
        hits.sort_by(|&a, &b| {
            let dist = |index: u32| {
                let p = self.photos[index as usize].mercator;
                (p[0] - point[0]).powi(2) + (p[1] - point[1]).powi(2)
            };
            dist(a).total_cmp(&dist(b)).then_with(|| {
                self.photos[a as usize]
                    .path
                    .cmp(&self.photos[b as usize].path)
            })
        });
        hits
    }

    pub fn query_box(&self, min: [f64; 2], max: [f64; 2], range: (i64, i64)) -> Vec<PathBuf> {
        self.query_viewport(min, max, range)
            .into_iter()
            .map(|index| self.photos[index as usize].path.clone())
            .collect()
    }
}

impl Default for SpatialIndex {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::{
        GeoPhoto, SpatialIndex, hover_radius_mercator, latlon_to_mercator, mercator_to_latlon,
    };

    fn photo(name: &str, lat: f64, lon: f64, timestamp: i64) -> GeoPhoto {
        GeoPhoto {
            path: PathBuf::from(name),
            lat,
            lon,
            mercator: latlon_to_mercator(lat, lon),
            timestamp,
            orientation: 1,
        }
    }

    #[test]
    fn mercator_round_trip_and_clamping() {
        assert_eq!(latlon_to_mercator(0.0, 0.0), [0.5, 0.5]);
        let north_pole_side = latlon_to_mercator(89.0, 0.0);
        assert!(
            north_pole_side[1].abs() < 0.01,
            "clamped y = {}",
            north_pole_side[1]
        );
        for (lat, lon) in [
            (48.858333, 2.294444),
            (40.7128, -74.006),
            (-33.856784, 151.215297),
        ] {
            let (back_lat, back_lon) = mercator_to_latlon(latlon_to_mercator(lat, lon));
            assert!((back_lat - lat).abs() < 1e-9, "lat {lat} -> {back_lat}");
            assert!((back_lon - lon).abs() < 1e-9, "lon {lon} -> {back_lon}");
        }
    }

    fn sample_index() -> SpatialIndex {
        let mut index = SpatialIndex::new();
        index.push(photo("paris.jpg", 48.858333, 2.294444, 100));
        index.push(photo("london.jpg", 51.5074, -0.1278, 200));
        index.push(photo("london2.jpg", 51.5074, -0.1278, 300));
        index.push(photo("sydney.jpg", -33.856784, 151.215297, 200));
        index
    }

    #[test]
    fn viewport_query_includes_and_excludes() {
        let index = sample_index();
        // Europe quadrant (lon -10..20, lat 40..55 in mercator space).
        let min = latlon_to_mercator(40.0, -10.0);
        let max = latlon_to_mercator(55.0, 20.0);
        let hits = index.query_viewport([min[0], max[1]], [max[0], min[1]], (0, 1000));
        assert_eq!(hits.len(), 3);
        assert!(!hits.contains(&3)); // sydney excluded
    }

    #[test]
    fn queries_post_filter_by_timestamp() {
        let index = sample_index();
        let min = latlon_to_mercator(40.0, -10.0);
        let max = latlon_to_mercator(55.0, 20.0);
        let hits = index.query_viewport([min[0], max[1]], [max[0], min[1]], (150, 250));
        assert_eq!(hits.len(), 1);
        assert_eq!(
            index.photos()[hits[0] as usize].path,
            PathBuf::from("london.jpg")
        );
    }

    #[test]
    fn nearest_stack_orders_by_distance_then_path() {
        let index = sample_index();
        let point = latlon_to_mercator(51.5074, -0.1278);
        let stack = index.query_nearest_stack(point, 0.01, (0, 1000));
        assert_eq!(stack.len(), 2);
        // Identical coordinates: path tie-break is deterministic.
        assert_eq!(
            index.photos()[stack[0] as usize].path,
            PathBuf::from("london.jpg")
        );
        assert_eq!(
            index.photos()[stack[1] as usize].path,
            PathBuf::from("london2.jpg")
        );
        // Radius cutoff far from everything.
        let nowhere = latlon_to_mercator(0.0, 0.0);
        assert!(
            index
                .query_nearest_stack(nowhere, 0.001, (0, 1000))
                .is_empty()
        );
    }

    #[test]
    fn box_query_returns_paths_in_index_order() {
        let index = sample_index();
        let min = latlon_to_mercator(40.0, -10.0);
        let max = latlon_to_mercator(55.0, 20.0);
        let paths = index.query_box([min[0], max[1]], [max[0], min[1]], (0, 1000));
        assert_eq!(
            paths,
            [
                PathBuf::from("paris.jpg"),
                PathBuf::from("london.jpg"),
                PathBuf::from("london2.jpg"),
            ]
        );
    }

    #[test]
    fn hover_radius_scales_with_viewport_span() {
        // 0.2 mercator across 1000 px -> 12 px is 0.0024 mercator units.
        let r = hover_radius_mercator([0.4, 0.4], [0.6, 0.6], 1000.0, 12.0);
        assert!((r - 0.0024).abs() < 1e-12, "radius {r}");
        // Degenerate widths never produce inf/NaN.
        let zero = hover_radius_mercator([0.4, 0.4], [0.6, 0.6], 0.0, 12.0);
        assert!(zero.is_finite() && zero > 0.0);
    }

    #[test]
    fn bulk_rebuild_preserves_queries() {
        let mut index = sample_index();
        let point = latlon_to_mercator(51.5074, -0.1278);
        let before = index.query_nearest_stack(point, 0.01, (0, 1000));
        index.bulk_rebuild();
        assert_eq!(index.query_nearest_stack(point, 0.01, (0, 1000)), before);
        assert_eq!(index.len(), 4);
    }
}
