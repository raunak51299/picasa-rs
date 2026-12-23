//! GPS density map: lazy-initialized on first switch to Map mode.
//! Nothing in this module runs at photo-viewer startup.

pub mod cache;
pub mod cached_tiles;
pub mod heatmap;
pub mod markers;
pub mod scanner;
pub mod spatial;
pub mod timeline;
pub mod ui;

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, mpsc};
use std::time::Instant;

use winit::event_loop::EventLoopProxy;

use crate::app::UserEvent;
use crate::loader::decoder::Thumbnail;
use crate::map::scanner::{ScanMsg, ScanRequest, spawn_scan};
use crate::map::spatial::SpatialIndex;

const MAP_THUMB_LIMIT: usize = 64;

/// Hovered stack of co-located photos (nearest first, path tie-break).
#[derive(Clone, Debug)]
pub struct HoverState {
    pub stack: Vec<PathBuf>,
    pub index: usize,
    /// Bucket this hover came from (ring identity + pin source).
    pub bucket_anchor: [f64; 2],
    pub photo_indices: Vec<u32>,
}

/// A pinned co-located stack shown as the thumbnail drawer. Indices
/// are into `index.photos()`, sorted by (timestamp, path); trimmed
/// against the timeline filter each frame (dismissed when empty).
#[derive(Clone, Debug)]
pub struct PinnedStack {
    pub anchor_mercator: [f64; 2],
    pub photo_indices: Vec<u32>,
    /// Set when a new stack is pinned; the drawer consumes it to
    /// reset its scroll position to the top.
    pub reset_scroll: bool,
}

/// What an `Esc` press does in Map mode, by priority.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MapEscAction {
    CancelBoxDrag,
    CloseContextMenu,
    DismissPinnedStack,
    ExitToPhoto,
}

/// Which map layers are shown. Session-only (not persisted): `Auto`
/// crossfades heatmap → markers across zoom 11–13 (see
/// `heatmap::heatmap_opacity`/`markers_opacity`); `Heat`/`Pins` pin
/// one layer at every zoom.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum MapLayerMode {
    #[default]
    Auto,
    Heat,
    Pins,
}

/// Whether a click on a multi-photo bucket drill-zooms to the bucket
/// instead of pinning its stack drawer: only in `Auto` at the pure
/// heatmap end of the crossfade. The `<= 11.0` (not `<`) is a safeguard
/// so a hotspot clicked right at the boundary still drills (entry
/// zoom 10.5 opens safely below it). Single-photo buckets never reach
/// here — they always open directly.
pub fn should_drill_down(zoom: f64, mode: MapLayerMode) -> bool {
    mode == MapLayerMode::Auto && zoom <= 11.0
}

/// Esc priority: cancel box drag → close context menu → dismiss
/// pinned stack → exit Map mode.
pub fn map_esc_action(box_drag: bool, menu_open: bool, pinned: bool) -> MapEscAction {
    if box_drag {
        MapEscAction::CancelBoxDrag
    } else if menu_open {
        MapEscAction::CloseContextMenu
    } else if pinned {
        MapEscAction::DismissPinnedStack
    } else {
        MapEscAction::ExitToPhoto
    }
}

/// Whether the map context menu should be rendered this frame.
///
/// egui only opens its popup on the right-button *release*
/// (`secondary_clicked`), and drops the popup at end of frame if
/// `context_menu` was not called that frame to keep it open. So the
/// menu must be rendered on the release frame and on every frame egui
/// reports it open — including frames where the pointer has left the
/// bucket and is travelling toward a menu item (that is what feeds
/// `keep_popup_open`). Before release (press still in flight) there is
/// nothing to render yet.
pub fn context_menu_should_show(
    suppressed: bool,
    has_target: bool,
    egui_open: bool,
    secondary_clicked: bool,
) -> bool {
    !suppressed && has_target && (egui_open || secondary_clicked)
}

/// Whether the snapshotted context-menu target should be dropped after
/// syncing with egui's popup state this frame.
///
/// The snapshot is taken on right-*press*, but egui's popup opens only
/// on release, so `is_open` is still false on the press frame: the
/// target must survive that frame (and any redraw while the button is
/// held, `secondary_down`). It expires when an open popup closes
/// (item click / click outside) or when the button was released
/// without opening (released outside the widget), so a stale target
/// can never resurrect a menu later.
pub fn context_menu_target_expired(was_open: bool, is_open: bool, secondary_down: bool) -> bool {
    !is_open && (was_open || !secondary_down)
}

/// In-progress Shift+drag box selection (screen points are logical egui
/// points; endpoints are converted through the frame's Projector).
#[derive(Clone, Copy, Debug)]
pub struct BoxDrag {
    pub start_px: egui::Pos2,
    pub start_mercator: [f64; 2],
    pub current_px: egui::Pos2,
}

#[derive(Clone, Debug, PartialEq)]
pub enum MapStatus {
    Idle,
    Scanning { done: usize, total: usize },
    Ready { geotagged: usize, scanned: usize },
    Failed(String),
}

pub struct ScanHandle {
    pub rx: mpsc::Receiver<ScanMsg>,
    pub cancel: Arc<AtomicBool>,
    pub root: PathBuf,
    pub started: Instant,
}

impl Drop for ScanHandle {
    fn drop(&mut self) {
        // Signal-only cancellation: the scanner thread is detached and
        // observes the flag at its next per-entry/per-file check. It is
        // never joined — joining would freeze the UI thread behind a
        // scanner stuck in a single slow/network file read. A superseded
        // scan cannot overwrite its replacement's cache: it re-checks
        // the flag immediately before saving, and saves are atomic
        // unique-tmp renames whose entries are size/mtime-revalidated on
        // the next scan.
        self.cancel.store(true, Ordering::Relaxed);
    }
}

/// Identity of everything the timeline scope count depends on: photo
/// generation, active range, and the nav listing (its mutation
/// generation, length, storage address, and end entries — the address
/// distinguishes wholesale listing replacements that reuse generation 0).
#[derive(Clone, Debug, PartialEq)]
pub struct TimelineScopeKey {
    pub generation: u64,
    pub range: (i64, i64),
    pub nav_generation: u64,
    pub nav_len: usize,
    pub nav_ptr: usize,
    pub nav_first: PathBuf,
    pub nav_last: PathBuf,
}

/// All map-mode state. Constructed lazily on the first Photo→Map toggle;
/// nothing here exists (or runs) during normal photo viewing.
pub struct MapState {
    pub index: SpatialIndex,
    /// Active timeline filter, inclusive. `(0, 0)` means "unset" (the next
    /// completed scan fills it with the photos' full range).
    pub time_range: (i64, i64),
    /// Axis window shown by the timeline histogram, inclusive.
    /// `(0, 0)` means "unset" (full range, like `time_range`).
    pub timeline_view: (i64, i64),
    pub include_subfolders: bool,
    /// Heatmap/marker layer mode (session-only, default `Auto`).
    pub layer_mode: MapLayerMode,
    pub hover: Option<HoverState>,
    pub box_drag: Option<BoxDrag>,
    pub box_paths: Option<Vec<PathBuf>>,
    /// Mercator bounds of the completed box selection, kept drawn on
    /// the map until Clear (or a new drag/scan).
    pub box_bounds: Option<([f64; 2], [f64; 2])>,
    /// Screen-space marker buckets for the current viewport (cached
    /// behind `MarkerCacheKey`; positions re-projected per frame).
    pub marker_cache: Option<(
        crate::map::markers::MarkerCacheKey,
        Arc<Vec<crate::map::markers::MarkerBucket>>,
    )>,
    /// Pinned co-located stack shown as the thumbnail drawer.
    pub pinned_stack: Option<PinnedStack>,
    /// Last frame's pinned-drawer rect (click/wheel isolation).
    pub pinned_drawer_rect: Option<egui::Rect>,
    /// Last frame's timeline panel rect (click isolation).
    pub timeline_panel_rect: Option<egui::Rect>,
    pub map_thumbs: HashMap<PathBuf, egui::TextureHandle>,
    thumb_order: VecDeque<PathBuf>,
    pub thumb_wanted: HashSet<PathBuf>,
    /// Last path a hover thumbnail was requested for (one request per
    /// displayed path; errored requests are not retried in a loop).
    pub hover_thumb_path: Option<PathBuf>,
    /// Last frame's hover-card rect; while the pointer is inside it
    /// (or a context menu is open) the hover stack is kept alive, so
    /// moving from a dot to the top-right card/menu cannot clear it.
    pub hover_card_rect: Option<egui::Rect>,
    pub context_menu_open: bool,
    /// Bucket the open context menu is bound to (snapshotted on
    /// right-press so cursor drift cannot retarget the actions).
    pub context_menu_target: Option<crate::map::markers::MarkerBucket>,
    /// Set by Esc-close: suppresses reopening the popup until the
    /// next right-press (egui's internal popup state may lag ours).
    pub context_menu_suppressed: bool,
    /// Rendered frames since the last hover-stack hit (or card/menu
    /// keepalive). The stack is cleared only after this exceeds the
    /// grace count, so moving from a dot to the top-right card does
    /// not clear it. Frame-based (not wall-time): egui renders
    /// on-demand, so idle parked time must not eat the grace.
    pub hover_miss_frames: u32,
    pub status: MapStatus,
    /// Center target `(lat, lon)` queued by scan completion, consumed by
    /// the map renderer (Task 9).
    pub pending_center: Option<(f64, f64)>,
    /// When true, the next completed scan centers on the current photo.
    pub center_on_current: bool,
    /// Whether the red pin marking the current photo is shown.
    /// Reset to true on every entry to Map mode; cleared by a click
    /// on the map (pan drags and zoom gestures leave it alone).
    pub show_current_pin: bool,
    /// Set when a scan completes; consumed by `App::poll_map_scan`.
    pub scan_completed: bool,
    /// Active basemap source: online `HttpTiles`, or `CachedTiles`
    /// when cached-only mode is on (see `ensure_tiles`).
    pub tiles: Option<Box<dyn walkers::Tiles + Send + Sync>>,
    /// Mode the current tile source was built for (`None` = no source
    /// yet); a mismatch makes `ensure_tiles` rebuild it.
    pub tiles_cached_only: Option<bool>,
    /// One-shot tile-cache cleanup thread (owned so it is accounted for,
    /// not fire-and-forget).
    pub tile_cleanup: Option<std::thread::JoinHandle<()>>,
    pub memory: walkers::MapMemory,
    /// `(lat, lon)` the walkers widget follows until the user drags.
    pub my_position: Option<(f64, f64)>,
    /// True when the view was parked at the world fallback because a
    /// completed scan found no geotagged photos; cleared when real
    /// photos take over centering.
    pub fallback_center: bool,
    pub scan: Option<ScanHandle>,
    /// Pointer press origin while a potential click is in flight.
    pub click_press: Option<egui::Pos2>,
    /// Mercator bounds of the last rendered map viewport (min, max in
    /// normalized [0, 1] space), written by the map widget and read by
    /// the timeline panel (rendered before it) to restrict
    /// histogram-hover highlighting to visible photos.
    pub viewport_mercator: Option<([f64; 2], [f64; 2])>,
    generation: u64,
    /// Bumped on every index mutation (heatmap cache key).
    pub photos_generation: u64,
    heatmap_key: Option<crate::map::heatmap::HeatmapCacheKey>,
    heatmap_points: Arc<Vec<crate::map::heatmap::PointInstance>>,
    /// `(generation, span, first bucket, buckets, full range)`;
    /// rebuilt when photos, zoom span, or panned-to buckets change.
    pub timeline_cache: Option<crate::map::timeline::TimelineCache>,
    /// Eased histogram normalization scale (see
    /// `timeline::smooth_scale`); 0 = unset, snaps to the max bucket.
    pub histogram_scale: f32,
    /// Axis span / photo generation the histogram scale was last
    /// snapped at (`u64::MAX` generation = never, forces a snap).
    pub histogram_span: Option<i64>,
    pub histogram_generation: u64,
    /// Accumulated wheel delta toward the next whole axis-zoom step
    /// (see `timeline::timeline_wheel_steps`).
    pub timeline_wheel_accum: f32,
    /// Memoized "View filtered (N)" count for the timeline panel, keyed
    /// by photo generation + filter range + listing identity, so a
    /// stationary frame does not recount the whole library every frame.
    pub timeline_scope_cache: Option<(TimelineScopeKey, usize)>,
    /// Active timeline drag (selection handle or axis pan).
    pub timeline_drag: Option<crate::map::timeline::TimelineDrag>,
}

impl MapState {
    pub fn new(include_subfolders: bool) -> Self {
        // walkers defaults MapMemory to zoom 16; entry zoom is 10.5 so
        // Auto opens cleanly on the pure heatmap (< 11), safely below
        // the crossfade boundary — a hotspot click right after opening
        // reliably drill-zooms (see `should_drill_down`).
        let mut memory = walkers::MapMemory::default();
        let _ = memory.set_zoom(10.5);
        Self {
            index: SpatialIndex::new(),
            time_range: (0, 0),
            timeline_view: (0, 0),
            include_subfolders,
            layer_mode: MapLayerMode::Auto,
            hover: None,
            box_drag: None,
            box_paths: None,
            box_bounds: None,
            marker_cache: None,
            pinned_stack: None,
            pinned_drawer_rect: None,
            timeline_panel_rect: None,
            map_thumbs: HashMap::new(),
            thumb_order: VecDeque::new(),
            thumb_wanted: HashSet::new(),
            hover_thumb_path: None,
            hover_card_rect: None,
            context_menu_open: false,
            context_menu_target: None,
            context_menu_suppressed: false,
            hover_miss_frames: 0,
            status: MapStatus::Idle,
            pending_center: None,
            center_on_current: false,
            show_current_pin: true,
            scan_completed: false,
            tiles: None,
            tiles_cached_only: None,
            tile_cleanup: None,
            memory,
            my_position: None,
            fallback_center: false,
            scan: None,
            click_press: None,
            viewport_mercator: None,
            generation: 0,
            photos_generation: 0,
            heatmap_key: None,
            heatmap_points: Arc::new(Vec::new()),
            timeline_cache: None,
            histogram_scale: 0.0,
            histogram_span: None,
            histogram_generation: u64::MAX,
            timeline_wheel_accum: 0.0,
            timeline_scope_cache: None,
            timeline_drag: None,
        }
    }

    pub fn start_scan(
        &mut self,
        root: PathBuf,
        recursive: bool,
        cache_path: Option<PathBuf>,
        proxy: Option<EventLoopProxy<UserEvent>>,
    ) {
        self.cancel_scan();
        self.generation += 1;
        if self.center_on_current {
            // Re-rooting at a new folder: forget the old folder's center
            // (or its world fallback) so scan completion can re-center.
            self.my_position = None;
            self.fallback_center = false;
        }
        let generation = self.generation;
        self.index.clear();
        self.photos_generation += 1;
        self.hover = None;
        self.hover_miss_frames = 0;
        self.hover_thumb_path = None;
        self.box_drag = None;
        self.box_paths = None;
        self.box_bounds = None;
        self.context_menu_target = None;
        self.context_menu_suppressed = false;
        self.pinned_stack = None;
        self.pinned_drawer_rect = None;
        let cancel = Arc::new(AtomicBool::new(false));
        let rx = spawn_scan(ScanRequest {
            root: root.clone(),
            recursive,
            generation,
            cancel: Arc::clone(&cancel),
            cache_path,
            proxy,
        });
        self.scan = Some(ScanHandle {
            rx,
            cancel,
            root,
            started: Instant::now(),
        });
        self.status = MapStatus::Scanning { done: 0, total: 0 };
    }

    pub fn cancel_scan(&mut self) {
        // Signal and detach (the dropped handle's Drop also sets the
        // flag): never join here — start_scan/cancel run on the UI
        // thread, and a scanner blocked in one slow file read would
        // freeze it. The superseded scan re-checks the flag before any
        // cache save, so it cannot overwrite its replacement's cache.
        self.scan = None;
        if matches!(self.status, MapStatus::Scanning { .. }) {
            self.status = MapStatus::Idle;
        }
    }

    fn finish_scan(&mut self, geotagged: usize, scanned: usize, started: Instant) {
        self.index.bulk_rebuild();
        self.photos_generation += 1;
        let full = self
            .index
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
        self.time_range = clamp_range_to_full(self.time_range, full);
        self.timeline_view = clamp_range_to_full(self.timeline_view, full);
        self.status = MapStatus::Ready { geotagged, scanned };
        self.scan_completed = true;
        log::info!(
            "map scan: {geotagged} geotagged / {scanned} files in {:.1}ms",
            started.elapsed().as_secs_f64() * 1000.0
        );
    }

    /// Drain pending scan messages. Returns true when anything changed
    /// (batches appended, progress moved, scan finished/disconnected).
    pub fn poll_scan(&mut self) -> bool {
        let Some(handle) = self.scan.take() else {
            return false;
        };
        let mut changed = false;
        let mut finished = false;
        let mut disconnected = false;
        loop {
            match handle.rx.try_recv() {
                Ok(ScanMsg::Batch(batch)) => {
                    for photo in batch {
                        self.index.push(photo);
                    }
                    self.photos_generation += 1;
                    changed = true;
                }
                Ok(ScanMsg::Progress { done, total }) => {
                    self.status = MapStatus::Scanning { done, total };
                    changed = true;
                }
                Ok(ScanMsg::Done { geotagged, scanned }) => {
                    self.finish_scan(geotagged, scanned, handle.started);
                    finished = true;
                    changed = true;
                    break;
                }
                Err(mpsc::TryRecvError::Empty) => break,
                Err(mpsc::TryRecvError::Disconnected) => {
                    disconnected = true;
                    changed = true;
                    break;
                }
            }
        }
        if finished {
            // self.scan stays None.
        } else if disconnected {
            log::warn!(
                "map scan ended unexpectedly (root {})",
                handle.root.display()
            );
            if matches!(self.status, MapStatus::Scanning { .. }) {
                self.status = MapStatus::Failed("scan ended unexpectedly".to_string());
            }
        } else {
            self.scan = Some(handle);
        }
        changed
    }

    /// Point the map at `(lat, lon)` and follow it until the user drags.
    pub fn center_on(&mut self, lat: f64, lon: f64) {
        self.my_position = Some((lat, lon));
        self.memory.center_at(walkers::lon_lat(lon, lat));
    }

    /// Build the tile source on first render (or when the mode
    /// changes). Online mode downloads through the disk cache + our
    /// UA; cached-only mode (`cached_only`) reads that same cache and
    /// never touches the network.
    pub fn ensure_tiles(&mut self, ctx: &egui::Context, tiles_dir: &Path, cached_only: bool) {
        if self.tiles.is_some() && self.tiles_cached_only == Some(cached_only) {
            return;
        }
        self.tiles_cached_only = Some(cached_only);
        if cached_only {
            log::info!(
                "map tiles: cached-only source from {} (no downloads)",
                tiles_dir.display()
            );
            self.tiles = Some(Box::new(crate::map::cached_tiles::CachedTiles::new(
                tiles_dir.to_path_buf(),
                ctx.clone(),
            )));
            return;
        }
        if let Err(error) = std::fs::create_dir_all(tiles_dir) {
            log::warn!(
                "could not create tile cache {}: {error}",
                tiles_dir.display()
            );
        }
        // One-shot bounded-cache pass (background thread; this runs
        // only once per session, never during Photo startup, and
        // never in cached-only mode — evicting the very tiles the
        // user asked to reuse offline would defeat the mode).
        if self.tile_cleanup.is_none() {
            self.tile_cleanup =
                crate::map::cache::spawn_tile_cache_cleanup(tiles_dir.to_path_buf());
        }
        let options = walkers::HttpOptions {
            cache: Some(tiles_dir.to_path_buf()),
            user_agent: Some(walkers::HeaderValue::from_static(concat!(
                env!("CARGO_PKG_NAME"),
                "/",
                env!("CARGO_PKG_VERSION")
            ))),
            ..Default::default()
        };
        self.tiles = Some(Box::new(walkers::HttpTiles::with_options(
            walkers::sources::OpenStreetMap,
            options,
            ctx.clone(),
        )));
    }

    /// Drop the active tile source (and its decoded-tile RAM cache);
    /// the next render rebuilds per the cached-only preference. Used
    /// when the mode toggles and after the on-disk cache is cleared.
    pub fn invalidate_tiles(&mut self) {
        self.tiles = None;
        self.tiles_cached_only = None;
    }

    /// Store a decoded hover thumbnail as an egui texture (cap with
    /// insertion-order eviction). Consumes the `thumb_wanted` marker.
    pub fn insert_map_thumb(&mut self, thumb: &Thumbnail, ctx: &egui::Context) {
        let path = thumb.path.clone();
        if self.map_thumbs.contains_key(&path) {
            self.thumb_order.retain(|p| p != &path);
        }
        let image = egui::ColorImage::from_rgba_unmultiplied(
            [thumb.width as usize, thumb.height as usize],
            &thumb.rgba,
        );
        let handle = ctx.load_texture(
            format!("map-thumb:{}", path.display()),
            image,
            egui::TextureOptions::LINEAR,
        );
        self.map_thumbs.insert(path.clone(), handle);
        self.thumb_order.push_back(path.clone());
        self.thumb_wanted.remove(&path);
        while self.map_thumbs.len() > MAP_THUMB_LIMIT {
            let Some(oldest) = self.thumb_order.pop_front() else {
                break;
            };
            if oldest != path {
                self.map_thumbs.remove(&oldest);
            }
        }
    }

    /// Cycle the displayed photo within the hover stack (arrow keys).
    pub fn cycle_hover(&mut self, delta: isize) {
        if let Some(hover) = &mut self.hover {
            hover.index = cycle_index(hover.index, delta, hover.stack.len());
        }
    }
}

/// `%LOCALAPPDATA%\picasa-rs\tiles` (sibling of the GPS cache file).
pub fn tiles_dir() -> Option<PathBuf> {
    crate::map::cache::cache_file_path()
        .and_then(|path| path.parent().map(|parent| parent.join("tiles")))
}

/// Clamp a timeline range into a scan's full range. `(0, 0)` means
/// unset and becomes `full`; a degenerate `full` wins outright.
fn clamp_range_to_full(range: (i64, i64), full: (i64, i64)) -> (i64, i64) {
    if range == (0, 0) || full == (0, 0) {
        return full;
    }
    let start = range.0.clamp(full.0, full.1);
    let end = range.1.clamp(full.0, full.1);
    (start.min(end), start.max(end))
}

/// Intersect a filtered path set with the current folder listing, in
/// listing order. Subfolder paths (recursive scans) are excluded: a scope
/// only ever steps through the current folder (map root follows viewer).
pub fn scope_intersection(filtered: &[PathBuf], nav: &[PathBuf]) -> Vec<PathBuf> {
    let wanted: HashSet<&Path> = filtered.iter().map(PathBuf::as_path).collect();
    nav.iter()
        .filter(|path| wanted.contains(path.as_path()))
        .cloned()
        .collect()
}

/// Count-only form of `scope_intersection` for per-frame UI labels: same
/// membership test, but clones no paths.
pub fn scope_count(filtered: &[PathBuf], nav: &[PathBuf]) -> usize {
    let wanted: HashSet<&Path> = filtered.iter().map(PathBuf::as_path).collect();
    nav.iter()
        .filter(|path| wanted.contains(path.as_path()))
        .count()
}

/// Next hover-stack index when cycling `delta` from `current`
/// (wrapping). Empty stack → 0.
pub fn cycle_index(current: usize, delta: isize, len: usize) -> usize {
    if len == 0 {
        return 0;
    }
    (current as isize + delta).rem_euclid(len as isize) as usize
}

/// Next scope index when stepping `delta` from `current` (wrapping).
/// `None` when `current` is not in the scope.
pub fn scope_step(scope: &[PathBuf], current: &Path, delta: isize) -> Option<usize> {
    let position = scope.iter().position(|path| path.as_path() == current)?;
    let len = scope.len() as isize;
    Some((position as isize + delta).rem_euclid(len) as usize)
}

/// Photo to open when a scoped selection is viewed in Photo mode:
/// the current photo when it is in the scope (keep your place),
/// otherwise the first scoped photo (scopes are in listing order).
/// `None` for an empty scope.
pub fn scope_open_target<'a>(scope: &'a [PathBuf], current: Option<&Path>) -> Option<&'a PathBuf> {
    if let Some(path) = current
        && let Some(found) = scope.iter().find(|candidate| candidate.as_path() == path)
    {
        return Some(found);
    }
    scope.first()
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::sync::mpsc;

    use super::{
        MapEscAction, MapLayerMode, MapState, ScanHandle, context_menu_should_show,
        context_menu_target_expired, cycle_index, map_esc_action, scope_count, scope_intersection,
        scope_open_target, scope_step, should_drill_down,
    };
    use crate::map::spatial::{GeoPhoto, latlon_to_mercator};

    fn photo(name: &str, timestamp: i64) -> GeoPhoto {
        GeoPhoto {
            path: PathBuf::from(name),
            lat: 48.858333,
            lon: 2.294444,
            mercator: latlon_to_mercator(48.858333, 2.294444),
            timestamp,
            orientation: 1,
        }
    }

    #[test]
    fn new_map_state_starts_at_zoom_10_5_in_auto_layer() {
        // walkers' MapMemory default zoom is 16; the map must open at the
        // documented entry zoom 10.5 — cleanly inside the pure-heatmap
        // band (< 11) in Auto, not on the crossfade boundary, so a
        // hotspot click right after opening reliably drill-zooms.
        let state = MapState::new(false);
        assert_eq!(state.memory.zoom(), 10.5);
        assert_eq!(state.layer_mode, MapLayerMode::Auto);
    }

    #[test]
    fn cached_only_ensure_tiles_builds_once_and_invalidate_resets() {
        let mut state = MapState::new(false);
        let ctx = egui::Context::default();
        let dir =
            std::env::temp_dir().join(format!("picasa-rs-ensure-tiles-{}", std::process::id()));
        state.ensure_tiles(&ctx, &dir, true);
        assert!(state.tiles.is_some());
        assert_eq!(state.tiles_cached_only, Some(true));
        // Same mode again: source kept (no rebuild, no cleanup pass).
        state.ensure_tiles(&ctx, &dir, true);
        assert!(state.tiles.is_some());
        assert!(state.tile_cleanup.is_none());
        state.invalidate_tiles();
        assert!(state.tiles.is_none());
        assert_eq!(state.tiles_cached_only, None);
    }

    #[test]
    fn drill_down_only_in_auto_at_or_below_zoom_11() {
        assert!(should_drill_down(10.5, MapLayerMode::Auto));
        assert!(should_drill_down(11.0, MapLayerMode::Auto));
        assert!(!should_drill_down(11.1, MapLayerMode::Auto));
        assert!(!should_drill_down(14.0, MapLayerMode::Auto));
        assert!(!should_drill_down(10.5, MapLayerMode::Heat));
        assert!(!should_drill_down(10.5, MapLayerMode::Pins));
    }

    #[test]
    fn poll_scan_applies_batches_then_done_sets_full_range() {
        use crate::map::scanner::ScanMsg;
        use std::sync::Arc;
        use std::sync::atomic::AtomicBool;

        let mut state = MapState::new(false);
        let (tx, rx) = mpsc::channel();
        state.scan = Some(ScanHandle {
            rx,
            cancel: Arc::new(AtomicBool::new(false)),
            root: PathBuf::from("photos"),
            started: std::time::Instant::now(),
        });
        tx.send(ScanMsg::Batch(vec![
            photo("a.jpg", 100),
            photo("b.jpg", 300),
        ]))
        .unwrap();
        tx.send(ScanMsg::Progress { done: 2, total: 2 }).unwrap();
        tx.send(ScanMsg::Done {
            geotagged: 2,
            scanned: 2,
        })
        .unwrap();

        assert!(state.poll_scan());
        assert_eq!(state.index.len(), 2);
        assert_eq!(state.time_range, (100, 300));
        assert!(state.scan_completed);
        assert!(state.scan.is_none());
    }

    #[test]
    fn poll_scan_clamps_timeline_view_into_full_range() {
        use crate::map::scanner::ScanMsg;
        use std::sync::Arc;
        use std::sync::atomic::AtomicBool;

        let mut state = MapState::new(false);
        state.time_range = (0, 10_000);
        state.timeline_view = (0, 10_000);
        let (tx, rx) = mpsc::channel();
        state.scan = Some(ScanHandle {
            rx,
            cancel: Arc::new(AtomicBool::new(false)),
            root: PathBuf::from("photos"),
            started: std::time::Instant::now(),
        });
        tx.send(ScanMsg::Batch(vec![
            photo("a.jpg", 100),
            photo("b.jpg", 300),
        ]))
        .unwrap();
        tx.send(ScanMsg::Done {
            geotagged: 2,
            scanned: 2,
        })
        .unwrap();

        assert!(state.poll_scan());
        assert_eq!(state.time_range, (100, 300));
        assert_eq!(state.timeline_view, (100, 300));
    }

    #[test]
    fn cancel_scan_detaches_instead_of_joining_a_blocked_scanner() {
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::sync::{Arc, mpsc};
        use std::time::Duration;

        let mut state = MapState::new(false);
        let (_tx, rx) = mpsc::channel();
        let gate = Arc::new(AtomicBool::new(false));
        let scanner_gate = Arc::clone(&gate);
        // Detached "blocked scanner": stands in for a thread stuck in one
        // slow file read. The gate releases it after the outcome is known.
        std::thread::spawn(move || {
            while !scanner_gate.load(Ordering::Relaxed) {
                std::thread::sleep(Duration::from_millis(2));
            }
        });
        let cancel = Arc::new(AtomicBool::new(false));
        state.scan = Some(ScanHandle {
            rx,
            cancel: Arc::clone(&cancel),
            root: PathBuf::from("photos"),
            started: std::time::Instant::now(),
        });
        state.status = super::MapStatus::Scanning { done: 0, total: 0 };

        let outcome = std::thread::scope(|scope| {
            let (done_tx, done_rx) = mpsc::channel();
            scope.spawn(move || {
                state.cancel_scan();
                let _ = done_tx.send(());
            });
            let result = done_rx.recv_timeout(Duration::from_secs(2));
            gate.store(true, Ordering::Relaxed);
            result
        });
        outcome.expect("cancel_scan must signal and detach, not join a blocked scanner");
        assert!(cancel.load(Ordering::Relaxed));
    }

    #[test]
    fn poll_scan_disconnect_marks_failed_without_panic() {
        use std::sync::Arc;
        use std::sync::atomic::AtomicBool;

        let mut state = MapState::new(false);
        let (tx, rx) = mpsc::channel();
        drop(tx);
        state.scan = Some(ScanHandle {
            rx,
            cancel: Arc::new(AtomicBool::new(false)),
            root: PathBuf::from("photos"),
            started: std::time::Instant::now(),
        });
        state.status = super::MapStatus::Scanning { done: 0, total: 0 };
        let _ = state.poll_scan();
        assert!(state.scan.is_none());
        assert!(matches!(state.status, super::MapStatus::Failed(_)));
    }

    #[test]
    fn map_esc_action_priority_order() {
        assert_eq!(
            map_esc_action(true, true, true),
            MapEscAction::CancelBoxDrag
        );
        assert_eq!(
            map_esc_action(false, true, true),
            MapEscAction::CloseContextMenu
        );
        assert_eq!(
            map_esc_action(false, false, true),
            MapEscAction::DismissPinnedStack
        );
        assert_eq!(
            map_esc_action(false, false, false),
            MapEscAction::ExitToPhoto
        );
    }

    #[test]
    fn context_menu_rendered_on_release_and_while_open_only() {
        // Press in flight (snapshot taken, popup not open yet): nothing
        // to render until the release.
        assert!(!context_menu_should_show(false, true, false, false));
        // Release frame: egui opens the popup now.
        assert!(context_menu_should_show(false, true, false, true));
        // Cursor has left the bucket, travelling to a menu item, but
        // egui still reports the popup open: must keep rendering or
        // egui purges it at end of frame.
        assert!(context_menu_should_show(false, true, true, false));
        // No target bucket (right-click on empty map), Esc-suppressed,
        // or popup closed again: never render.
        assert!(!context_menu_should_show(false, false, true, true));
        assert!(!context_menu_should_show(true, true, true, true));
        assert!(!context_menu_should_show(false, true, false, false));
    }

    #[test]
    fn context_menu_target_survives_press_frame_expires_on_close() {
        // Right-press frame: egui popup not open yet (opens on
        // release), button still down — the snapshot must survive or
        // the menu can never outlive the pointer leaving the bucket.
        assert!(!context_menu_target_expired(false, false, true));
        // Open (release frame and every frame after, cursor anywhere).
        assert!(!context_menu_target_expired(false, true, false));
        assert!(!context_menu_target_expired(true, true, false));
        // Popup closed by an item click / click outside: drop it.
        assert!(context_menu_target_expired(true, false, false));
        // Released without opening (outside the widget): drop the
        // stale snapshot instead of leaking it into a later frame.
        assert!(context_menu_target_expired(false, false, false));
    }

    #[test]
    fn cycle_index_wraps_within_stack() {
        assert_eq!(cycle_index(0, 1, 3), 1);
        assert_eq!(cycle_index(2, 1, 3), 0, "wraps forward past the end");
        assert_eq!(cycle_index(0, -1, 3), 2, "wraps backward past the start");
        assert_eq!(cycle_index(1, -1, 3), 0);
        assert_eq!(cycle_index(0, 1, 1), 0, "single entry stays");
        assert_eq!(cycle_index(0, 1, 0), 0, "empty stack is 0");
        assert_eq!(cycle_index(0, -1, 0), 0, "empty stack is 0 either way");
    }

    #[test]
    fn scope_intersection_keeps_nav_order_and_excludes_subfolders() {
        let nav = vec![
            PathBuf::from("a.jpg"),
            PathBuf::from("b.jpg"),
            PathBuf::from("c.jpg"),
        ];
        let filtered = vec![
            PathBuf::from("c.jpg"),
            PathBuf::from("sub/d.jpg"),
            PathBuf::from("b.jpg"),
        ];
        assert_eq!(
            scope_intersection(&filtered, &nav),
            vec![PathBuf::from("b.jpg"), PathBuf::from("c.jpg")]
        );
        assert!(scope_intersection(&[PathBuf::from("x.jpg")], &nav).is_empty());
        assert_eq!(scope_count(&filtered, &nav), 2);
        assert_eq!(scope_count(&[PathBuf::from("x.jpg")], &nav), 0);
        assert_eq!(scope_count(&filtered, &[]), 0);
    }

    #[test]
    fn scope_step_wraps_within_scope() {
        let scope = vec![PathBuf::from("a.jpg"), PathBuf::from("b.jpg")];
        assert_eq!(scope_step(&scope, &PathBuf::from("a.jpg"), 1), Some(1));
        assert_eq!(scope_step(&scope, &PathBuf::from("b.jpg"), 1), Some(0));
        assert_eq!(scope_step(&scope, &PathBuf::from("b.jpg"), -1), Some(0));
        assert_eq!(scope_step(&scope, &PathBuf::from("gone.jpg"), 1), None);
        let single = vec![PathBuf::from("only.jpg")];
        assert_eq!(scope_step(&single, &PathBuf::from("only.jpg"), 1), Some(0));
        assert_eq!(scope_step(&single, &PathBuf::from("only.jpg"), -1), Some(0));
    }

    #[test]
    fn scope_open_target_prefers_current_then_first_scoped() {
        // Opening a scoped selection in Photo mode: keep showing the
        // current photo when it is in scope; otherwise open the first
        // scoped photo (scope is in listing order). Empty scope: None.
        let scope = vec![
            PathBuf::from("a.jpg"),
            PathBuf::from("b.jpg"),
            PathBuf::from("c.jpg"),
        ];
        assert_eq!(
            scope_open_target(&scope, Some(std::path::Path::new("b.jpg"))).unwrap(),
            &PathBuf::from("b.jpg")
        );
        assert_eq!(
            scope_open_target(&scope, Some(std::path::Path::new("z.jpg"))).unwrap(),
            &PathBuf::from("a.jpg")
        );
        assert_eq!(
            scope_open_target(&scope, None).unwrap(),
            &PathBuf::from("a.jpg")
        );
        assert!(scope_open_target(&[], Some(std::path::Path::new("a.jpg"))).is_none());
        assert!(scope_open_target(&[], None).is_none());
    }
}
