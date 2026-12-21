//! Distance-based cache eviction.

use std::ops::Range;
use std::path::PathBuf;

use super::filmstrip::range_distance;
use super::{App, THUMB_CACHE_LIMIT};

impl App {
    pub(super) fn evict_photo_cache(&mut self) {
        let current = self.nav.current();
        let entries: Vec<(PathBuf, usize)> = self
            .photos
            .keys()
            .map(|path| (path.clone(), self.nav.index_of(path).unwrap_or(usize::MAX)))
            .collect();
        let limit = self.preferences.photo_cache_radius * 2 + 1;
        for path in eviction_targets(&entries, current, None, limit) {
            self.photos.remove(&path);
        }

        // Large photos make the entry count a poor proxy for memory use, so
        // also enforce a byte budget (the current photo is always kept).
        let sized: Vec<(PathBuf, usize, u64)> = self
            .photos
            .iter()
            .map(|(path, photo)| {
                // Retained bytes cover every GPU level the photo holds:
                // the fit level plus the full level when present.
                let full_bytes = photo
                    .full_dimensions()
                    .map(|(width, height)| texture_bytes(width, height))
                    .unwrap_or(0);
                (
                    path.clone(),
                    self.nav.index_of(path).unwrap_or(usize::MAX),
                    texture_bytes(photo.texture_width, photo.texture_height)
                        .saturating_add(full_bytes),
                )
            })
            .collect();
        let budget = self.preferences.photo_cache_budget_bytes();
        let dropped = budget_targets(&sized, current, budget);
        let dropped_bytes: u64 = sized
            .iter()
            .filter(|(path, _, _)| dropped.contains(path))
            .map(|(_, _, bytes)| *bytes)
            .sum();
        for path in &dropped {
            self.photos.remove(path);
        }
        let retained: u64 = sized
            .iter()
            .map(|(_, _, bytes)| *bytes)
            .sum::<u64>()
            .saturating_sub(dropped_bytes);
        log::info!(
            "photo cache: {} photos, {retained} bytes retained (budget {budget}), {} thumbnails",
            self.photos.len(),
            self.thumbs.len()
        );
    }

    pub(super) fn evict_thumb_cache(&mut self) {
        let current = self.nav.current();
        let entries: Vec<(PathBuf, usize)> = self
            .thumbs
            .keys()
            .map(|path| (path.clone(), self.nav.index_of(path).unwrap_or(usize::MAX)))
            .collect();
        for path in eviction_targets(
            &entries,
            current,
            self.thumb_viewport.as_ref(),
            THUMB_CACHE_LIMIT,
        ) {
            // Dropping the handle frees the egui texture.
            self.thumbs.remove(&path);
        }
    }
}

/// Whether a cached fit level is smaller than what the current fit
/// box requires for this photo (the box grew, or a degenerate 1x1
/// level was cached while minimised). Oversized levels are kept: they
/// are sharper than needed and re-decoding on every shrink would
/// churn. `texture_*` are raw level dims; display dims are oriented,
/// so the level's oriented dims are recovered by aspect matching.
pub(super) fn fit_level_undersized(
    display_width: u32,
    display_height: u32,
    texture_width: u32,
    texture_height: u32,
    box_width: u32,
    box_height: u32,
) -> bool {
    let expected = crate::loader::decoder::fit_dimensions_within(
        display_width,
        display_height,
        box_width,
        box_height,
    );
    let err_normal = (texture_width as u64)
        .saturating_mul(display_height as u64)
        .abs_diff((display_width as u64).saturating_mul(texture_height as u64));
    let err_swapped = (texture_height as u64)
        .saturating_mul(display_height as u64)
        .abs_diff((display_width as u64).saturating_mul(texture_width as u64));
    let level = if err_swapped < err_normal {
        (texture_height, texture_width)
    } else {
        (texture_width, texture_height)
    };
    level.0 + 2 < expected.0 || level.1 + 2 < expected.1
}

/// Approximate GPU memory of an RGBA8 texture including its mip chain.
fn texture_bytes(width: u32, height: u32) -> u64 {
    u64::from(width)
        .saturating_mul(u64::from(height))
        .saturating_mul(4)
        .saturating_mul(4)
        / 3
}

/// Paths to drop, furthest from `current` first, until the remaining entries
/// fit in `budget` bytes. The entry at `current` is never dropped.
fn budget_targets(entries: &[(PathBuf, usize, u64)], current: usize, budget: u64) -> Vec<PathBuf> {
    let mut total: u64 = entries.iter().map(|(_, _, bytes)| bytes).sum();
    if total <= budget {
        return Vec::new();
    }

    let mut ranked: Vec<&(PathBuf, usize, u64)> = entries
        .iter()
        .filter(|(_, index, _)| *index != current)
        .collect();
    ranked
        .sort_by_key(|(path, index, _)| (std::cmp::Reverse(index.abs_diff(current)), path.clone()));

    let mut dropped = Vec::new();
    for (path, _, bytes) in ranked {
        if total <= budget {
            break;
        }
        total -= bytes;
        dropped.push(path.clone());
    }
    dropped
}

/// Return the cached paths to drop so at most `limit` entries remain, furthest
/// from `current` and the visible viewport first. The current photo is always
/// dropped last, even when a visible tile ties it at distance zero. Paths that
/// are no longer in the folder sort last.
fn eviction_targets(
    entries: &[(PathBuf, usize)],
    current: usize,
    viewport: Option<&Range<usize>>,
    limit: usize,
) -> Vec<PathBuf> {
    let limit = limit.max(1);
    if entries.len() <= limit {
        return Vec::new();
    }

    let mut ranked: Vec<&(PathBuf, usize)> = entries.iter().collect();
    ranked.sort_by_key(|(path, index)| {
        (
            std::cmp::Reverse(range_distance(*index, current, viewport)),
            *index == current,
            path.clone(),
        )
    });

    ranked
        .into_iter()
        .take(entries.len() - limit)
        .map(|(path, _)| path.clone())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::{budget_targets, eviction_targets, fit_level_undersized};
    use std::path::PathBuf;

    #[test]
    fn fit_level_undersized_only_when_the_box_outgrew_the_level() {
        // 4000x3000 display, level fitted to an 1689x864 box: (1152,864).
        assert!(!fit_level_undersized(4000, 3000, 1152, 864, 1689, 864));
        // Box grew (2560x1440): expected (1920,1440) -> undersized.
        assert!(fit_level_undersized(4000, 3000, 1152, 864, 2560, 1440));
        // Box shrank: level is larger than needed, keep it (no churn).
        assert!(!fit_level_undersized(4000, 3000, 1152, 864, 800, 600));
        // Minimise-poisoned 1x1 level against any real box.
        assert!(fit_level_undersized(4000, 3000, 1, 1, 1689, 864));
        // Swapped orientation: display 3000x4000, raw level (864,648)
        // is exactly fit for 1689x864 (oriented (648,864)).
        assert!(!fit_level_undersized(3000, 4000, 864, 648, 1689, 864));
        // Swapped and undersized: raw (432,324) vs expected oriented.
        assert!(fit_level_undersized(3000, 4000, 432, 324, 1689, 864));
    }

    #[test]
    fn byte_budget_drops_far_photos_but_never_the_current_one() {
        let cached = vec![
            (PathBuf::from("a.jpg"), 0, 400),
            (PathBuf::from("b.jpg"), 1, 400),
            (PathBuf::from("c.jpg"), 5, 400),
        ];
        assert_eq!(budget_targets(&cached, 0, 800), [PathBuf::from("c.jpg")]);
        assert_eq!(
            budget_targets(&cached, 0, 1),
            [PathBuf::from("c.jpg"), PathBuf::from("b.jpg")]
        );
        assert!(budget_targets(&cached, 0, 1200).is_empty());
    }

    fn entries(indices: &[usize]) -> Vec<(PathBuf, usize)> {
        indices
            .iter()
            .map(|&index| (PathBuf::from(format!("photo{index}.jpg")), index))
            .collect()
    }

    #[test]
    fn eviction_drops_the_furthest_entries_first() {
        let cached = entries(&[0, 1, 5, 9]);
        assert_eq!(
            eviction_targets(&cached, 0, None, 2),
            [PathBuf::from("photo9.jpg"), PathBuf::from("photo5.jpg")]
        );
    }

    #[test]
    fn eviction_does_nothing_within_the_limit() {
        let cached = entries(&[0, 1, 2]);
        assert!(eviction_targets(&cached, 1, None, 3).is_empty());
        assert!(eviction_targets(&cached, 1, None, 10).is_empty());
    }

    #[test]
    fn eviction_keeps_the_visible_strip_near_its_scroll_position() {
        let cached = entries(&[0, 50, 60, 90]);
        assert_eq!(
            eviction_targets(&cached, 0, Some(&(55..65)), 2),
            [PathBuf::from("photo90.jpg"), PathBuf::from("photo50.jpg")]
        );
    }

    #[test]
    fn eviction_never_drops_the_current_photo_even_if_the_viewport_scores_it_equally() {
        let cached = entries(&[0, 205]);
        assert_eq!(
            eviction_targets(&cached, 0, Some(&(200..210)), 1),
            [PathBuf::from("photo205.jpg")]
        );
    }
}
